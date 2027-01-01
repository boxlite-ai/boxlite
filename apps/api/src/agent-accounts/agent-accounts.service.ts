// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException, ConflictException, Injectable, Logger, ServiceUnavailableException } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { DataSource, type EntityManager } from 'typeorm'
import { OnAsyncEvent } from '../common/decorators/on-async-event.decorator'
import type { TransactionalEvent } from '../common/events/transactional.event'
import { SealingKeys } from '../common/utils/sealed'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import type { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'
import { UserEvents } from '../user/constants/user-events.constant'
import type { UserLinkedEvent } from '../user/events/user-linked.event'
import { checkedFields, keyModels } from './key-provider.client'
import {
  agentModels,
  type Fields,
  isKeyProvider,
  type KeyCredential,
  KEY_PROVIDERS,
  keyProvider,
  type KeyProviderId,
} from './key-providers'
import { CredentialRefused, FIRST_CLIENT_ID, OPENAI_API, OpenAiClient, type SignInAttempt } from './openai.client'

export type Person = { organizationId: string; userId: string }
/** Accounts that are a key, and not a sign-in. */
export type KeyAccount = 'openai' | KeyProviderId
export type Provider = 'chatgpt' | KeyAccount
export const PROVIDERS: Provider[] = ['chatgpt', 'openai', ...(Object.keys(KEY_PROVIDERS) as KeyProviderId[])]
/** Listed so the page can say that they come later. */
const PLANNED = ['copilot', 'grok-build']
/** Plans that a person signs in to inside each agent. BoxLite never sees the sign-in. */
const IN_THE_BOX = ['claude', 'google', 'muse-plan']
export const isProvider = (value: string): value is Provider => PROVIDERS.includes(value as Provider)

/** What a request to the provider needs. `api` is OpenAI's address, which its two accounts use. */
export type Credential = { api: string; token: string; fields?: Fields }

export type AgentAccount = {
  provider: string
  /** `in_box` is a plan that the person signs in to inside each agent, so there is nothing to connect. */
  status: 'connected' | 'expired' | 'none' | 'in_box' | 'unavailable'
  /** Why an account that BoxLite offers cannot be used here. */
  message?: string
  connected_at?: string
  expires_at?: string
  models: Record<string, string[]>
}

/** The person has to connect the account again before anything can use it. */
export class AccountNotConnected extends ConflictException {
  constructor() {
    super('This account is not connected. Connect it again in Agent accounts.')
  }
}

/** Members share their Boxes, and OpenAI does not allow one person's plan to answer another person's requests. */
export class PlanNotShared extends ConflictException {
  constructor() {
    super('A ChatGPT plan works only in an organization where you are the only member. Use an API key here.')
  }
}

type ChatGpt = { clientId: string; subject: string; idToken: string; access?: string; refresh?: string }
type Row = {
  id: string
  credential: string
  status: 'connected' | 'expired'
  connected_at: Date
  renew_at: Date | null
  expires_at: Date | null
}

const RENEW_EARLY_SECONDS = 5 * 60
const REFRESH_TOKEN_DAYS = 30
const MODELS_FRESH_MS = 5 * 60_000

/** One person's own accounts in one organization. Their credentials never leave the server, except to the provider. */
@Injectable()
export class AgentAccountsService {
  private readonly logger = new Logger(AgentAccountsService.name)
  private readonly renewals = new Map<string, Promise<string>>()
  private readonly listed = new Map<string, { until: number; models: string[] }>()

  constructor(
    private readonly db: DataSource,
    private readonly config: TypedConfigService,
    private readonly openai: OpenAiClient,
  ) {}

  async list(who: Person, shared?: boolean): Promise<AgentAccount[]> {
    shared ??= await this.shared(who)
    const accounts = await Promise.all(
      PROVIDERS.map(async (provider): Promise<AgentAccount> => {
        if (!this.available(provider)) return { provider, status: 'unavailable', models: {} }
        const row = await this.find(this.db, who, provider)
        if (shared && provider === 'chatgpt')
          return {
            provider,
            status: 'unavailable',
            message: new PlanNotShared().message,
            ...(row && { connected_at: row.connected_at.toISOString() }),
            models: {},
          }
        if (!row) return { provider, status: 'none', models: {} }
        let status = row.status
        let models: string[] = []
        if (status === 'connected')
          try {
            models = await this.models(who, provider)
          } catch (error) {
            // Without its models the account stays connected: the provider may only be slow.
            if (error instanceof AccountNotConnected) status = 'expired'
          }
        return {
          provider,
          status,
          connected_at: row.connected_at.toISOString(),
          ...(row.expires_at && { expires_at: row.expires_at.toISOString() }),
          models: agentModels(
            provider,
            models,
            isKeyProvider(provider) ? this.open<KeyCredential>(who, provider, row)?.fields : undefined,
            this.config.get('agentAccounts.pairs'),
          ),
        }
      }),
    )
    const types = this.config.get('agentAccounts.types')
    const plans = IN_THE_BOX.map((provider): AgentAccount => {
      const offered = types?.includes(provider)
      if (shared && offered)
        return {
          provider,
          status: 'unavailable',
          models: {},
          message:
            'Members share Boxes. Use an API key here or switch to an organization where you are the only member.',
        }
      return { provider, status: offered ? 'in_box' : 'unavailable', models: {} }
    })
    // ChatGPT already has a separate account entry. Only show the CLI when it can open.
    if (!shared && types?.includes('codex-cli')) plans.push({ provider: 'codex-cli', status: 'in_box', models: {} })
    return [
      ...accounts,
      ...plans,
      ...PLANNED.map((provider): AgentAccount => ({ provider, status: 'unavailable', models: {} })),
    ]
  }

  async connectKey(who: Person, provider: KeyAccount, key: string, entered?: Fields): Promise<void> {
    this.requireAvailable(provider)
    const keyed = keyProvider(provider)
    const fields = keyed && checkedFields(keyed, entered)
    await this.askModels(provider, { token: key, fields }).catch((error) => {
      if (!(error instanceof CredentialRefused)) throw error
      throw new BadRequestException(`${keyed?.name ?? 'OpenAI'} did not accept this key.`)
    })
    await this.save(who, provider, { key, ...(fields && { fields }) }, null, null)
  }

  /** Where the person signs in. The answer comes back to {@link completeSignIn}. */
  async startSignIn(who: Person): Promise<string> {
    this.requireAvailable('chatgpt')
    await this.requireAllowed(who, 'chatgpt')
    // An expired account keeps its client ID, so OpenAI treats this as the same installation.
    const row = await this.find(this.db, who, 'chatgpt')
    const known = row && this.open<ChatGpt>(who, 'chatgpt', row)
    const attempt: SignInAttempt = {
      clientId: this.config.get('agentAccounts.openaiClientId') ?? known?.clientId ?? FIRST_CLIENT_ID,
      redirectUri: this.config.getOrThrow('agentAccounts.openaiRedirectUri'),
      verifier: randomBytes(32).toString('base64url'),
      nonce: randomBytes(16).toString('base64url'),
    }
    // The organization is part of `state`, so the page that gets the answer knows where to send it.
    const state = `${who.organizationId}.${randomBytes(32).toString('base64url')}`
    await this.db.query('DELETE FROM agent_account_attempt WHERE expires_at <= now()')
    await this.db.query(
      `INSERT INTO agent_account_attempt (state_hash, org_id, user_id, attempt, expires_at)
       VALUES ($1, $2, $3, $4, now() + interval '15 minutes')`,
      [
        stateHash(state),
        who.organizationId,
        who.userId,
        this.keys().seal(JSON.stringify(attempt), this.binding(who, 'chatgpt')),
      ],
    )
    const [host] = await this.db.query('SELECT id FROM agent_account_host')
    return this.openai.signInUrl(attempt, state, `urn:uuid:${host.id}`, known?.idToken)
  }

  /** Works once, within 15 minutes, and only for the person who started it. */
  async completeSignIn(who: Person, answer: { code: string; state: string; clientId?: string }): Promise<void> {
    this.requireAvailable('chatgpt')
    await this.requireAllowed(who, 'chatgpt')
    const refused = () => new ConflictException('This sign-in did not work. Connect ChatGPT again.')
    const [rows] = await this.db.query(
      `DELETE FROM agent_account_attempt
       WHERE state_hash = $1 AND org_id = $2 AND user_id = $3 AND expires_at > now() RETURNING attempt`,
      [stateHash(answer.state), who.organizationId, who.userId],
    )
    if (!rows.length) throw refused()
    const attempt = JSON.parse(this.keys().unseal(rows[0].attempt, this.binding(who, 'chatgpt'))) as SignInAttempt
    if (attempt.clientId === FIRST_CLIENT_ID) {
      if (!answer.clientId || answer.clientId === FIRST_CLIENT_ID) throw refused()
      attempt.clientId = answer.clientId
    } else if (answer.clientId && answer.clientId !== attempt.clientId) throw refused()
    // From here on OpenAI has a session. Every way out that does not save it has to end it.
    let session: string | undefined
    try {
      const tokens = await this.openai.exchange(attempt, answer.code)
      const { access, refresh, idToken, subject, expiresIn } = tokens
      session = refresh
      const row = await this.find(this.db, who, 'chatgpt')
      const current = row && this.open<ChatGpt>(who, 'chatgpt', row)
      if (current && current.subject !== subject)
        throw new ConflictException('This is a different ChatGPT account. Remove the current one first.')
      const credential = { clientId: attempt.clientId, subject, idToken, access, refresh }
      await this.save(who, 'chatgpt', credential, expiresIn, REFRESH_TOKEN_DAYS)
    } catch (error) {
      if (error instanceof CredentialRefused) session = error.issued
      if (session) await this.openai.revoke(attempt.clientId, session)
      if (!(error instanceof CredentialRefused)) throw error
      this.logger.warn(`ChatGPT sign-in refused: ${error.message}`)
      throw refused()
    }
  }

  /** Asks the provider now, so a wrong or withdrawn credential shows. */
  async test(who: Person, provider: Provider): Promise<void> {
    this.requireAvailable(provider)
    await this.models(who, provider, true)
  }

  /** Deletes the account. Answers whether the provider confirmed that it ended the session too. */
  async remove(who: Person, provider: Provider): Promise<boolean> {
    const [rows] = await this.db.query(
      'DELETE FROM agent_account WHERE org_id = $1 AND user_id = $2 AND provider = $3 RETURNING *',
      [who.organizationId, who.userId, provider],
    )
    return rows.length ? this.endSession(who, provider, rows[0]) : true
  }

  @OnAsyncEvent({ event: OrganizationEvents.USER_REMOVED })
  async handleUserRemoved(event: OrganizationUserRemovedEvent): Promise<void> {
    const people = [event.organizationId, event.userId]
    // The membership may still be there. The lock makes a sign-in that ends now wait, and then find it gone.
    await event.entityManager.query(
      'SELECT 1 FROM organization_user WHERE "organizationId" = $1 AND "userId" = $2 FOR UPDATE',
      people,
    )
    await this.forget(event, 'org_id = $1 AND user_id = $2', people)
  }

  /** The memberships have moved by now, so a sign-in that ends meanwhile is not saved. */
  @OnAsyncEvent({ event: UserEvents.LINKED })
  async handleUserLinked(event: UserLinkedEvent): Promise<void> {
    await this.forget(event, 'user_id = $1', [event.userId])
  }

  /** Deletes accounts with the caller's transaction, and ends their sessions once it is committed. */
  private async forget(event: TransactionalEvent, where: string, values: string[]): Promise<void> {
    await event.entityManager.query(`DELETE FROM agent_account_attempt WHERE ${where}`, values)
    const [rows] = await event.entityManager.query(`DELETE FROM agent_account WHERE ${where} RETURNING *`, values)
    event.afterCommit(async () => {
      for (const row of rows)
        await this.endSession({ organizationId: row.org_id, userId: row.user_id }, row.provider, row)
    })
  }

  /** Seals again with the first key what an older one sealed, so that the older one can leave the list. */
  @Cron(CronExpression.EVERY_HOUR, { name: 'agent-accounts-reseal', waitForCompletion: true })
  async reseal(): Promise<void> {
    if (!this.config.get('agentAccounts.encryptionKeys')) return
    const rows = await this.db.query(
      'SELECT id, org_id, user_id, provider, credential FROM agent_account WHERE NOT starts_with(credential, $1)',
      [this.keys().prefix],
    )
    let unreadable = 0
    for (const row of rows) {
      const who = { organizationId: row.org_id, userId: row.user_id }
      const held = this.open(who, row.provider, row)
      if (!held) unreadable++
      // A renewal or a new sign-in may have replaced it meanwhile. That one is sealed already.
      else
        await this.db.query(
          `UPDATE agent_account SET credential = $5
           WHERE org_id = $1 AND user_id = $2 AND provider = $3 AND credential = $4`,
          [row.org_id, row.user_id, row.provider, row.credential, this.close(who, row.provider, row.id, held)],
        )
    }
    if (rows.length)
      this.logger.log(`Sealed ${rows.length - unreadable} accounts with the first key; no key opens ${unreadable}`)
  }

  /**
   * What a request to the provider needs. Every use of an account comes through here. After the provider
   * answers 401, pass the token it `refused` to get a newer one. Do so only for a request that BoxLite
   * wrote; for any other, `test` the account.
   */
  async credential(who: Person, provider: Provider, refused?: string): Promise<Credential> {
    this.requireAvailable(provider)
    await this.requireAllowed(who, provider)
    const row = await this.find(this.db, who, provider)
    if (row?.status !== 'connected') throw new AccountNotConnected()
    const api = this.api(provider)
    const held = this.open(who, provider, row)
    if (!held) throw new AccountNotConnected()
    if ('key' in held) {
      if (held.key !== refused) return { api, token: held.key, fields: held.fields }
      await this.expire(this.db, who, provider, row, held)
      throw new AccountNotConnected()
    }
    if (held.access && held.access !== refused && !isDue(row)) return { api, token: held.access }
    // One exchange, and one database connection, however many requests wait for it here.
    const id = this.binding(who, provider)
    let renewal = this.renewals.get(id)
    if (!renewal) {
      renewal = this.renew(who, provider, refused).finally(() => this.renewals.delete(id))
      this.renewals.set(id, renewal)
    }
    return { api, token: await renewal }
  }

  async models(who: Person, provider: Provider, fresh = false): Promise<string[]> {
    const id = this.binding(who, provider)
    const used = await this.credential(who, provider)
    const kept = this.listed.get(id)
    if (!fresh && kept && kept.until > Date.now()) return kept.models
    const models = await this.askModels(provider, used).catch(async (error) => {
      if (!(error instanceof CredentialRefused)) throw error
      this.listed.delete(id)
      const renewed = await this.credential(who, provider, used.token)
      return this.askModels(provider, renewed).catch(async (again) => {
        if (!(again instanceof CredentialRefused)) throw again
        await this.giveUp(who, provider, renewed.token)
        throw new AccountNotConnected()
      })
    })
    for (const [key, { until }] of this.listed) if (until <= Date.now()) this.listed.delete(key)
    this.listed.set(id, { until: Date.now() + MODELS_FRESH_MS, models })
    return models
  }

  /** For a token that the provider refuses even though it is new. Renewing it again would change nothing. */
  async giveUp(who: Person, provider: Provider, token: string): Promise<void> {
    const row = await this.find(this.db, who, provider)
    const held = row && this.open(who, provider, row)
    if (!held || ('key' in held ? held.key : held.access) !== token) return
    if (await this.expire(this.db, who, provider, row, held)) await this.endSession(who, provider, row)
  }

  /** The row stays locked during the exchange, because a refresh token works once. */
  private async renew(who: Person, provider: Provider, refused?: string): Promise<string> {
    // What OpenAI issued and no committed row holds yet.
    let unsaved: { clientId: string; refresh: string } | undefined
    const token = await this.db
      .transaction(async (tx) => {
        await tx.query("SET LOCAL lock_timeout = '12s'")
        const row = await this.find(tx, who, provider, true)
        if (row?.status !== 'connected') return null
        const held = this.open<ChatGpt>(who, provider, row)
        if (!held) return null
        // Another API instance renewed it while this one waited.
        if (held.access && held.access !== refused && !isDue(row)) return held.access
        try {
          const tokens = await this.openai.refresh(held.clientId, held.refresh ?? '')
          unsaved = { clientId: held.clientId, refresh: tokens.refresh }
          const next = {
            ...held,
            access: tokens.access,
            refresh: tokens.refresh,
            idToken: tokens.idToken ?? held.idToken,
          }
          await tx.query(
            `UPDATE agent_account SET credential = $4, renew_at = now() + $5 * interval '1 second',
             expires_at = now() + $6 * interval '1 day' WHERE org_id = $1 AND user_id = $2 AND provider = $3`,
            [
              who.organizationId,
              who.userId,
              provider,
              this.close(who, provider, row.id, next),
              tokens.expiresIn - RENEW_EARLY_SECONDS,
              REFRESH_TOKEN_DAYS,
            ],
          )
          return tokens.access
        } catch (error) {
          if (!(error instanceof CredentialRefused)) throw error
          if (error.issued) unsaved = { clientId: held.clientId, refresh: error.issued }
          this.logger.warn(`Renewing a ${provider} account failed: ${error.message}`)
          await this.expire(tx, who, provider, row, held)
          return null
        }
      })
      .catch(async (error) => {
        if (unsaved) await this.openai.revoke(unsaved.clientId, unsaved.refresh)
        if (error?.code === '55P03') throw new ServiceUnavailableException('The account is being renewed. Try again.')
        throw error
      })
    if (token) return token
    if (unsaved) await this.openai.revoke(unsaved.clientId, unsaved.refresh)
    throw new AccountNotConnected()
  }

  private async find(
    db: DataSource | EntityManager,
    who: Person,
    provider: Provider,
    lock = false,
  ): Promise<Row | undefined> {
    const [row] = await db.query(
      `SELECT * FROM agent_account WHERE org_id = $1 AND user_id = $2 AND provider = $3${lock ? ' FOR UPDATE' : ''}`,
      [who.organizationId, who.userId, provider],
    )
    return row
  }

  /** Saves only for a member. Its lock on the membership makes a removal that runs meanwhile end first, or wait. */
  private async save(
    who: Person,
    provider: Provider,
    credential: ChatGpt | KeyCredential,
    expiresIn: number | null,
    days: number | null,
  ) {
    this.listed.delete(this.binding(who, provider))
    const id = randomUUID()
    await this.db.transaction(async (tx) => {
      const [saved] = await tx.query(
        `INSERT INTO agent_account (id, org_id, user_id, provider, credential, status, renew_at, expires_at)
       SELECT $7, "organizationId", "userId", $3, $4, 'connected', now() + $5 * interval '1 second',
         now() + $6 * interval '1 day'
       FROM organization_user WHERE "organizationId" = $1 AND "userId" = $2 FOR KEY SHARE
       ON CONFLICT (org_id, user_id, provider) DO UPDATE SET status = 'connected',
       connected_at = now(), renew_at = EXCLUDED.renew_at, expires_at = EXCLUDED.expires_at RETURNING id`,
        [
          who.organizationId,
          who.userId,
          provider,
          this.close(who, provider, id, credential),
          expiresIn === null ? null : expiresIn - RENEW_EARLY_SECONDS,
          days,
          id,
        ],
      )
      if (!saved) throw new ConflictException('You are not a member of this organization any more.')
      // A reconnect keeps the ID that running Boxes reference. The upsert holds its lock until commit.
      if (saved.id !== id)
        await tx.query('UPDATE agent_account SET credential = $2 WHERE id = $1', [
          saved.id,
          this.close(who, provider, saved.id, credential),
        ])
    })
  }

  /** Forgets what no longer works, and answers whether it did. A new credential may have replaced it meanwhile. */
  private async expire(
    db: DataSource | EntityManager,
    who: Person,
    provider: Provider,
    row: Row,
    held: ChatGpt | KeyCredential,
  ): Promise<boolean> {
    const rest = 'key' in held ? { key: '' } : { clientId: held.clientId, subject: held.subject, idToken: held.idToken }
    const [, changed] = await db.query(
      `UPDATE agent_account SET status = 'expired', credential = $5, renew_at = NULL, expires_at = NULL
       WHERE org_id = $1 AND user_id = $2 AND provider = $3 AND credential = $4`,
      [who.organizationId, who.userId, provider, row.credential, this.close(who, provider, row.id, rest)],
    )
    return changed > 0
  }

  private async endSession(who: Person, provider: Provider, row: Row): Promise<boolean> {
    this.listed.delete(this.binding(who, provider))
    const held = this.open(who, provider, row)
    if (!held) return false
    if ('key' in held || !held.refresh) return true
    return this.openai.revoke(held.clientId, held.refresh)
  }

  private askModels(provider: Provider, { token, fields }: Pick<Credential, 'token' | 'fields'>): Promise<string[]> {
    const keyed = keyProvider(provider)
    return keyed ? keyModels(keyed, { key: token, fields }) : this.openai.models(this.api(provider), token)
  }

  /** Where OpenAI's own accounts are used. {@link KEY_PROVIDERS} names the address of any other. */
  private api(provider: Provider): string {
    // A ChatGPT token goes to OpenAI only, whatever server the operator chose for API keys.
    return provider === 'chatgpt' ? OPENAI_API : (this.config.get('agentAccounts.openaiApiUrl') ?? OPENAI_API)
  }

  private available(provider: Provider): boolean {
    if (!this.config.get('agentAccounts.encryptionKeys')) return false
    if (isKeyProvider(provider)) return this.config.get('agentAccounts.types')?.includes(provider) ?? false
    if (provider === 'openai') return true
    const redirect = this.config.get('agentAccounts.openaiRedirectUri')
    if (!redirect) return false
    // OpenAI lets an installation register itself only when the answer returns to the same computer.
    return !!this.config.get('agentAccounts.openaiClientId') || redirect.startsWith('http://127.0.0.1:')
  }

  private requireAvailable(provider: Provider) {
    if (!this.available(provider)) throw new ConflictException('This account is not available yet.')
  }

  /** Asked each time, because someone may join after the plan was connected. */
  async shared(who: Person): Promise<boolean> {
    const others = await this.db.query(
      'SELECT 1 FROM organization_user WHERE "organizationId" = $1 AND "userId" <> $2 LIMIT 1',
      [who.organizationId, who.userId],
    )
    return !!others.length
  }

  private async requireAllowed(who: Person, provider: Provider): Promise<void> {
    if (provider === 'chatgpt' && (await this.shared(who))) throw new PlanNotShared()
  }

  private keys(): SealingKeys {
    return new SealingKeys(this.config.get('agentAccounts.encryptionKeys'), 'AGENT_ACCOUNT_ENCRYPTION_KEYS')
  }
  /**
   * What an account's encryption is tied to. An API from before {@link KEY_PROVIDERS} sends every account it can
   * decrypt to OpenAI, so after a rollback the extra word keeps it from reading another provider's key.
   */
  private binding(who: Person, provider: Provider): string {
    const own = provider in KEY_PROVIDERS ? ['own provider'] : []
    return JSON.stringify([who.organizationId, who.userId, provider, ...own])
  }
  private close(who: Person, provider: Provider, id: string, value: ChatGpt | KeyCredential): string {
    // Older readers understand the same credential fields under the same outer binding.
    return this.keys().seal(JSON.stringify({ ...value, scope: 'personal', accountId: id }), this.binding(who, provider))
  }
  /** Nothing when its key is not in the list, so the person connects again. */
  private open<T extends ChatGpt | KeyCredential>(who: Person, provider: Provider, row: Row): T | null {
    try {
      const { scope, accountId, ...value } = JSON.parse(this.keys().unseal(row.credential, this.binding(who, provider)))
      if ((scope !== undefined || accountId !== undefined) && (scope !== 'personal' || accountId !== row.id))
        return null
      return value
    } catch {
      return null
    }
  }
}

const isDue = (row: Row) => !!row.renew_at && row.renew_at.getTime() <= Date.now()
const stateHash = (state: string) => createHash('sha256').update(state).digest('hex')
